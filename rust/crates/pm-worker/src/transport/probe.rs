//! One-shot diagnostic. The probe can receive a lease; it never executes it.
use super::{Error, Host};
use reqwest::{header::AUTHORIZATION, Method, Url};
use serde_json::{json, Value};
use std::{net::IpAddr, time::Duration};

/// Probe a literal loopback Host using the existing Worker transport configuration.
pub fn probe_loopback(url: &str, worker: &str, token: &str) -> Result<Value, Error> {
    probe_target(url, worker, token, false)
}

/// Probe an HTTPS or loopback HTTP Host (used by `pm-worker --probe-host` and `release-smoke`).
pub fn probe_host(url: &str, worker: &str, token: &str) -> Result<Value, Error> {
    probe_target(url, worker, token, true)
}

fn probe_target(url: &str, worker: &str, token: &str, allow_https: bool) -> Result<Value, Error> {
    let base = Url::parse(url).map_err(|_| Error::Configuration)?;
    let hostname = base
        .host_str()
        .unwrap_or("")
        .trim_start_matches('[')
        .trim_end_matches(']');
    let literal_loopback = hostname.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    let allowed_url = if allow_https {
        base.scheme() == "https"
            || (base.scheme() == "http"
                && (literal_loopback || hostname.eq_ignore_ascii_case("localhost")))
    } else {
        literal_loopback
    };
    if !allowed_url
        || worker.len() > 80
        || !worker
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !worker
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return Err(Error::Configuration);
    }
    let host = Host::new(url, token, Duration::from_secs(30))?;
    let instance = crate::nonce()?;
    let claim_id = crate::nonce()?;
    let call = |method, segments: &[&str], query: &[(&str, &str)], body: Option<&Value>| {
        let mut request = host
            .client
            .request(method, host.endpoint(segments)?)
            .header(AUTHORIZATION, host.authorization.clone());
        if !query.is_empty() {
            request = request.query(query);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().map_err(|_| Error::Transport)?;
        if !response.status().is_success() {
            return Err(Error::Status(response.status().as_u16()));
        }
        Host::read_reply(response)
    };
    let version = env!("CARGO_PKG_VERSION");
    let payload = json!({
        "worker_id": worker, "worker_version": version, "backend": "lean",
        "active_jobs": 0, "max_concurrency": 1, "memory_tier": "8g",
        "capabilities": {
            "only_own": true, "kinds": ["L1"], "classes": ["SHORT"],
            "protocol_version": 1, "worker_build_version": version,
            "selfcheck_instance": instance, "selfcheck": {"interval_seconds": 1800, "result": null}
        }
    });
    let heartbeat = call(Method::POST, &["heartbeat"], &[], Some(&payload));
    let retired = heartbeat
        .as_ref()
        .is_ok_and(|v| v["selfcheck_retired"] == true);
    let generation = heartbeat
        .as_ref()
        .ok()
        .and_then(|v| v["selfcheck_generation"].as_u64())
        .filter(|g| *g > 0);
    let heartbeat = if retired {
        json!({"ok":false,"error":"selfcheck_retired"})
    } else {
        step(heartbeat.and_then(|v| {
            if v.is_object() && v.get("ok").is_none_or(|ok| ok == true) {
                Ok(json!({"ok":true,"answered":true}))
            } else {
                Err(Error::InvalidReply)
            }
        }))
    };
    let policy = call(
        Method::GET,
        &["admission"],
        &[("worker_id", worker), ("tier", "basic")],
        None,
    );
    let admission = step(policy.and_then(describe_policy));
    let claim = if retired {
        json!({"ok":false,"error":"retired instance cannot claim"})
    } else {
        let mut body = json!({"worker_id":worker,"backend":"lean","kinds":["L1"],"classes":["SHORT"],"wait_seconds":0,"only_own":true,"claim_id":claim_id});
        if generation.is_some() {
            body["instance_id"] = json!(instance);
        }
        step(call(Method::POST, &["jobs", "claim"], &[], Some(&body)).and_then(describe_job))
    };
    let ok = [&heartbeat, &admission, &claim]
        .iter()
        .all(|v| v["ok"] == true);
    let mut report = json!({"probe":"host_compatibility","url":base.as_str().trim_end_matches('/'),"worker_id":worker,"tier":"basic","backend":"lean","worker_version":version,"protocol_version":1,"steps":{"heartbeat":heartbeat,"admission":admission,"claim":claim},"ok":ok});
    redact(&mut report, token);
    Ok(report)
}
fn describe_policy(policy: Value) -> Result<Value, Error> {
    let obj = policy.as_object().ok_or(Error::InvalidReply)?;
    let mut groups = obj
        .get("probes")
        .and_then(Value::as_object)
        .map(|probes| probes.keys().collect::<Vec<_>>())
        .unwrap_or_default();
    groups.sort_unstable();
    Ok(json!({
        "ok": true, "baseline_id": policy["baseline_id"].as_str(),
        "session_seconds": policy["session_seconds"].as_u64(), "probe_groups":groups,
        "challenge": obj.contains_key("admission_challenge")
    }))
}

fn describe_job(reply: Value) -> Result<Value, Error> {
    if reply["selfcheck_retired"] == true {
        return Err(Error::Retired);
    }
    let job = reply.get("job").ok_or(Error::InvalidReply)?;
    if job.is_null() {
        return Ok(json!({"ok": true,"claimed_job": false}));
    }
    let obj = job.as_object().ok_or(Error::InvalidReply)?;
    let id = obj
        .get("job_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| obj.get("task_id").and_then(Value::as_str));
    Ok(json!({"ok":true, "claimed_job":true, "job_id":id,
        "warning":"the probe claimed a job and will not run it; the Host reclaims the lease when it expires"}))
}

fn step(result: Result<Value, Error>) -> Value {
    match result {
        Ok(value) => value,
        Err(Error::Status(code)) => json!({"ok":false,"http_status":code}),
        Err(error) => json!({"ok":false,"error":error.to_string()}),
    }
}
fn redact(value: &mut Value, token: &str) {
    match value {
        Value::String(s) if s.contains(token) => *s = "[redacted]".into(),
        Value::Object(o) => o.values_mut().for_each(|v| redact(v, token)),
        Value::Array(a) => a.iter_mut().for_each(|v| redact(v, token)),
        _ => (),
    }
}
