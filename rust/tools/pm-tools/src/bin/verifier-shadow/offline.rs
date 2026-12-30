use super::{id, limited_json, Result, Scope};
use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::Duration;
use wait_timeout::ChildExt;

// Use files for both pipes so even a stuck child cannot block us before wait_timeout.
pub(super) fn invoke(scope: &Scope, op: &str, request: &Value) -> Result<Value> {
    use std::io::Seek;
    let mut input = tempfile::tempfile().map_err(|_| "temporary input unavailable")?;
    let mut output = tempfile::tempfile().map_err(|_| "temporary output unavailable")?;
    let mut cmd = Command::new(&scope.verifier);
    cmd.env_clear()
        .arg(op)
        .arg("--state-dir")
        .arg(&scope.state_dir);
    if op == "enqueue" {
        input
            .write_all(request.to_string().as_bytes())
            .and_then(|_| input.rewind())
            .map_err(|_| "queue input failed")?;
    } else {
        cmd.arg("--request-id")
            .arg(request["request_id"].as_str().ok_or("missing request id")?);
    }
    let mut child = cmd
        .stdin(input)
        .stdout(output.try_clone().map_err(|_| "queue output failed")?)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "verifier unavailable")?;
    match child.wait_timeout(Duration::from_secs(10)) {
        Ok(Some(status)) if status.success() => {}
        Ok(Some(_)) => return Err("queue rejected command"),
        _ => {
            let _ = child.kill();
            let _ = child.wait();
            return Err("queue timeout or wait failure");
        }
    }
    output.rewind().map_err(|_| "queue output failed")?;
    limited_json(output, 262144)
}

pub(super) fn reconcile(request: &Value, view: &Value) -> Result<Value> {
    if &view["request"] != request {
        return Err("request binding mismatch");
    }
    let receipt = &view["receipt"];
    let state = view["state"].as_str().ok_or("missing state")?;
    let attempts = view["attempts"].as_u64().ok_or("missing attempts")?;
    let history = view["attempt_history"]
        .as_array()
        .ok_or("missing history")?;
    let lease = &view["active_lease"];
    if attempts != history.len() as u64 + u64::from(state == "leased")
        || (state == "leased" && !lease.is_object())
        || (state != "leased" && !lease.is_null())
    {
        return Err("inconsistent lease history");
    }
    let outcome = match state {
        "completed" => {
            let last = history.last().ok_or("no attempt recorded")?;
            if receipt["trusted"] != false
                || !matches!(receipt["outcome"].as_str(), Some("not_run" | "infra_fault"))
                || !request
                    .as_object()
                    .ok_or("invalid request")?
                    .iter()
                    .all(|(k, v)| &receipt[k] == v)
                || receipt["attempt"] != attempts
                || receipt["epoch"].as_u64().unwrap_or(0) == 0
                || !["worker_id", "lease_id"]
                    .iter()
                    .all(|k| receipt[*k].as_str().is_some_and(id))
                || !["worker_id", "lease_id", "attempt", "epoch", "outcome"]
                    .iter()
                    .all(|k| receipt[*k] == last[*k])
            {
                return Err("untrusted or mismatched offline receipt");
            }
            receipt["outcome"].clone()
        }
        "leased" | "queued" | "exhausted" if receipt.is_null() => Value::Null,
        _ => return Err("unexpected state or receipt"),
    };
    Ok(
        json!({"request_id":request["request_id"],"state":state,"attempts":attempts,
        "outcome":outcome,"verification_status":"unverified"}),
    )
}
