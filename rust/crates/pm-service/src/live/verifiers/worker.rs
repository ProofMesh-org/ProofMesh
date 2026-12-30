use serde_json::{json, Value};

pub(super) fn normalize_worker_row(raw: &Value, default_trusted: bool) -> Value {
    let mut obj = raw.as_object().cloned().unwrap_or_default();
    let trusted = obj
        .get("trusted")
        .and_then(Value::as_bool)
        .unwrap_or(default_trusted);
    let busy = obj
        .get("busy")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| obj.get("active_jobs").and_then(Value::as_i64).unwrap_or(0) > 0);
    let ready = obj.get("ready").and_then(Value::as_bool).unwrap_or(true);
    let status = obj
        .get("status")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| {
            if ready {
                "ONLINE".into()
            } else {
                "PROBING".into()
            }
        });
    obj.entry("status".to_string())
        .or_insert_with(|| Value::String(status.clone()));
    obj.insert("trusted".into(), Value::Bool(trusted));
    // The draft server reports readiness and busy state. The legacy bridge
    // reports shared-draft eligibility explicitly. Trust alone says neither.
    let shared = raw
        .get("participant_shared_drafts")
        .or_else(|| raw.pointer("/capabilities/participant_shared_drafts"))
        .and_then(Value::as_bool)
        .unwrap_or_else(|| !trusted && raw["ready"].is_boolean() && raw["busy"].is_boolean());
    obj.insert("participant_shared_drafts".into(), Value::Bool(shared));
    obj.entry("active_jobs".to_string())
        .or_insert(json!(i64::from(busy)));
    obj.entry("max_concurrency".to_string()).or_insert(json!(1));
    obj.entry("jobs_completed".to_string()).or_insert(json!(0));
    obj.entry("jobs_failed".to_string()).or_insert(json!(0));
    obj.entry("health_status".to_string()).or_insert_with(|| {
        Value::String(
            match status.as_str() {
                "ONLINE" => "HEALTHY",
                "PROBING" => "STARTING",
                "QUARANTINED" => "QUARANTINED",
                _ => "OFFLINE",
            }
            .into(),
        )
    });
    // Defense-in-depth: never surface a non-static worker with chronic
    // environment faults (e.g. 0 passes with >=10 env faults or >=50% fault rate)
    // as HEALTHY / ready=true even when talking to an unpatched upstream server.
    let is_static = obj.get("auth_kind").and_then(Value::as_str) == Some("static");
    let env_faults = obj
        .get("environment_faults")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let completed = obj
        .get("jobs_completed")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let failed = obj
        .get("jobs_failed")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let total_attempts = completed.saturating_add(failed);
    let chronic_env_faults = !is_static
        && env_faults >= 10
        && (completed == 0 || env_faults.saturating_mul(2) >= total_attempts);
    if chronic_env_faults && obj.get("health_status").and_then(Value::as_str) == Some("HEALTHY") {
        obj.insert("health_status".into(), Value::String("DEGRADED".into()));
        obj.insert("ready".into(), Value::Bool(false));
        obj.insert("trusted_dispatch".into(), Value::Bool(false));
        obj.insert("available_slots".into(), json!(0));
        obj.insert("available_trusted_slots".into(), json!(0));
        obj.insert("available_draft_slots".into(), json!(0));
        obj.insert(
            "degraded_reason".into(),
            Value::String("CHRONIC_ENV_FAULTS".into()),
        );
        obj.remove("effective_kinds");
    }
    obj.entry("probe_pending".to_string())
        .or_insert(Value::Bool(status == "PROBING"));
    if !obj.contains_key("last_heartbeat_at") {
        if let Some(seen) = obj.get("last_seen").and_then(Value::as_f64) {
            if seen > 0.0 {
                obj.insert("last_heartbeat_at".into(), json!(seen));
            }
        }
    }
    obj.entry("capabilities".to_string())
        .or_insert_with(|| json!({ "participant_shared_drafts": shared }));
    Value::Object(obj)
}
