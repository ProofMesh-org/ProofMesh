use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Hash the Python JSON representation (sorted keys, UTF-8, comma/colon spaces).
pub fn snapshot_etag(snapshot: &Value, public: bool) -> String {
    let mut state = snapshot.clone();
    if let Some(runtime) = state.get_mut("runtime").and_then(Value::as_object_mut) {
        runtime.remove("server_time");
        runtime.remove("uptime_seconds");
        runtime.remove("host_started_at");
    }
    for role in ["planners", "provers"] {
        if let Some(members) = state
            .pointer_mut(&format!("/online/{role}/members"))
            .and_then(Value::as_array_mut)
        {
            for member in members.iter_mut().filter_map(Value::as_object_mut) {
                member.remove("last_seen_at");
                member.remove("last_action");
            }
        }
    }
    let strip_volatile_worker_fields = |workers: &mut Vec<Value>| {
        for w in workers.iter_mut().filter_map(Value::as_object_mut) {
            for volatile in [
                "last_heartbeat_at",
                "last_seen",
                "capacity_expires_at",
                "hardware_at",
                "last_selfcheck",
                "selfcheck_due_at",
                "cooldown_until",
            ] {
                w.remove(volatile);
            }
        }
    };
    if let Some(pool) = state.pointer_mut("/online/verifiers") {
        if let Some(workers) = pool.get_mut("workers").and_then(Value::as_array_mut) {
            strip_volatile_worker_fields(workers);
        }
        if let Some(queued) = pool.get_mut("queued") {
            *queued = json!({"count":queued["count"]});
        }
    }
    if let Some(workers) = state
        .pointer_mut("/leaderboards/verifiers")
        .and_then(Value::as_array_mut)
    {
        strip_volatile_worker_fields(workers);
    }
    let mut encoded = String::new();
    python_json(&json!([public, state]), &mut encoded);
    format!("W/\"{}\"", hex::encode(Sha256::digest(encoded.as_bytes())))
}

pub(in crate::live) fn python_json(v: &Value, out: &mut String) {
    match v {
        Value::Object(o) => {
            out.push('{');
            for (i, (k, value)) in o.iter().collect::<BTreeMap<_, _>>().into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ")
                }
                out.push_str(&json!(k).to_string());
                out.push_str(": ");
                python_json(value, out);
            }
            out.push('}');
        }
        Value::Array(a) => {
            out.push('[');
            for (i, value) in a.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ")
                }
                python_json(value, out)
            }
            out.push(']');
        }
        Value::Number(n) if n.as_str().contains(['.', 'e', 'E']) => {
            if let Some(f) = n.as_f64() {
                let repr = format!("{f:?}");
                if let Some((m, e)) = repr.split_once('e') {
                    out.push_str(&format!("{m}e{:+03}", e.parse::<i32>().unwrap()));
                } else {
                    out.push_str(&repr);
                }
            } else {
                out.push_str(n.as_str());
            }
        }
        _ => out.push_str(&v.to_string()),
    }
}
