//! One-shot, explicitly scoped offline or trusted queue comparison. PM access stays read-only.

mod host;
mod offline;
#[path = "../verifier_shadow/remote.rs"]
mod remote;
#[cfg(test)]
mod tests;

use host::{envelope, get, origin};
use offline::{invoke, reconcile};
use pm_service::verifier::{
    lanes::{assemble_delivery_lean, is_specialized_lean},
    VerifierRequestEnvelope,
};
use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Scope {
    host: String,
    project_id: String,
    bench_id: String,
    capability: String,
    environment_id: String,
    /// Explicit opt-in. Legacy scopes never transmit delivery content.
    #[serde(default)]
    send_lean_payload: bool,
    #[serde(default)]
    reference: Option<Reference>,
    #[serde(default)]
    verifier: PathBuf,
    #[serde(default)]
    state_dir: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    request: VerifierRequestEnvelope,
    outcome: String,
}

fn compare(result: &mut Value, expected: &str) {
    result["comparison"] = json!(match result["outcome"].as_str() {
        Some(actual @ ("passed" | "failed")) if actual == expected => "agrees",
        Some("passed" | "failed") => "differs",
        _ => "inconclusive",
    });
}

fn id(value: &str) -> bool {
    pm_domain::is_valid_protocol_identifier(value)
}

fn limited_json(reader: impl Read, limit: u64) -> Result<Value> {
    let mut data = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut data)
        .map_err(|_| "read failed")?;
    if data.len() as u64 > limit {
        return Err("oversized response");
    }
    serde_json::from_slice(&data).map_err(|_| "invalid JSON")
}

fn run() -> Result<Value> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [op, file, delivery_id] = args.as_slice() else {
        return Err(
            "usage: verifier-shadow enqueue|status|dispatch|receipt SCOPE.json DELIVERY_ID",
        );
    };
    let remote = matches!(op.as_str(), "dispatch" | "receipt");
    if !remote && !matches!(op.as_str(), "enqueue" | "status") {
        return Err("unknown operation");
    }
    let config = limited_json(
        std::fs::File::open(file).map_err(|_| "scope file required")?,
        16384,
    )?;
    let mut scope: Scope = serde_json::from_value(config).map_err(|_| "invalid scope")?;
    scope.host = origin(&scope.host)?;
    if ![
        delivery_id,
        &scope.project_id,
        &scope.bench_id,
        &scope.environment_id,
        &scope.capability,
    ]
    .iter()
    .all(|s| id(s))
        || (!remote && (!scope.verifier.is_absolute() || !scope.state_dir.is_absolute()))
    {
        return Err("invalid scope, path or delivery id");
    }
    if !remote && (scope.send_lean_payload || scope.reference.is_some()) {
        return Err("payload comparison requires dispatch or receipt");
    }
    if remote && is_specialized_lean(&scope.capability) && !scope.send_lean_payload {
        return Err("explicit send_lean_payload opt-in required for this lane");
    }
    let token = std::env::var("PM_SHADOW_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .ok_or("missing PM_SHADOW_TOKEN")?;
    let client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| "HTTP client failed")?;
    let project = format!("{}/api/v4/projects/{}", scope.host, scope.project_id);
    let d = get(
        &client,
        &format!("{project}/deliveries/{delivery_id}"),
        &token,
    )?;
    let work = d["work_id"]
        .as_str()
        .filter(|s| id(s))
        .ok_or("invalid work id")?;
    let w = get(&client, &format!("{project}/work/{work}"), &token)?;
    let mut request = envelope(&scope, delivery_id, &d, &w)?;
    let mut payload = None;
    if scope.send_lean_payload {
        let prepared = assemble_delivery_lean(
            serde_json::from_value(request.clone()).map_err(|_| "invalid Lean request")?,
            d["kind"].as_str().ok_or("missing kind")?,
            &w["spec"],
            d["content"].as_str().ok_or("missing content")?,
        )
        .map_err(|_| "rejected Lean input")?
        .ok_or("no matching frozen Lean input")?;
        request = json!(prepared.request);
        payload = Some(json!(prepared));
    }
    if let Some(reference) = &scope.reference {
        if json!(reference.request) != request
            || !matches!(reference.outcome.as_str(), "passed" | "failed")
        {
            return Err("reference outcome or binding mismatch");
        }
    }
    let response = match op.as_str() {
        "dispatch" => remote::call(&client, "enqueue", &request, payload.as_ref())?,
        "receipt" => {
            let mut result = remote::call(&client, "status", &request, None)?;
            if scope.send_lean_payload {
                result["verification_status"] = json!("unverified");
                result["primary_status"] = d["verification_status"].clone();
            }
            if let Some(reference) = &scope.reference {
                compare(&mut result, &reference.outcome);
            }
            return Ok(result);
        }
        _ => invoke(&scope, op, &request)?,
    };
    if op == "status" {
        return reconcile(&request, &response);
    }
    if response["request_id"] != request["request_id"]
        || !matches!(response["status"].as_str(), Some("enqueued" | "replayed"))
    {
        return Err("invalid enqueue acknowledgement");
    }
    let mut result = json!({"request_id":request["request_id"],"status":response["status"],"verification_status":"unverified"});
    if scope.send_lean_payload {
        result["request"] = request;
    }
    Ok(result)
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(result) => {
            println!("{result}");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("verifier-shadow: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
