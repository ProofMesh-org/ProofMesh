//! One-shot, explicitly scoped offline or trusted queue comparison. PM access stays read-only.
#[path = "verifier_shadow/remote.rs"]
mod remote;
use pm_domain::projects::BenchManifest;
use pm_service::verifier::{
    lanes::{assemble_delivery_lean, specialized},
    VerifierRequestEnvelope,
};
use reqwest::blocking::Client;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;
use wait_timeout::ChildExt;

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
    (1..=128).contains(&value.len())
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_:.".contains(&c))
}

fn get(client: &Client, url: &str, token: &str) -> Result<Value> {
    let response = client
        .get(url)
        .bearer_auth(token)
        .send()
        .map_err(|_| "Host unreachable")?;
    if !response.status().is_success() {
        return Err("Host denied read or resource unavailable");
    }
    limited_json(response, 2_097_152)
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

fn envelope(scope: &Scope, delivery_id: &str, d: &Value, w: &Value) -> Result<Value> {
    if d["delivery_id"] != delivery_id
        || d["project_id"] != scope.project_id
        || d["bench_id"] != scope.bench_id
        || w["enabled"] != true
        || d["version"].as_u64().unwrap_or(0) == 0
        || d["version"] != w["work_version"]
        || ![
            "project_id",
            "bench_id",
            "work_id",
            "manifest_version",
            "delivery_id",
        ]
        .iter()
        .all(|k| d[*k] == w[*k])
        || !matches!(
            (w["status"].as_str(), d["review_status"].as_str()),
            (Some("SUBMITTED"), Some("pending")) | (Some("ACCEPTED"), Some("accepted"))
        )
    {
        return Err("inactive or mismatched delivery");
    }
    let manifest: BenchManifest =
        serde_json::from_value(w["manifest"].clone()).map_err(|_| "invalid manifest")?;
    manifest
        .validate_for(&scope.bench_id)
        .map_err(|_| "invalid manifest")?;
    if d["manifest_version"] != manifest.version || !id(&manifest.version) {
        return Err("manifest version mismatch");
    }
    let meta = manifest
        .delivery_kinds
        .get(d["kind"].as_str().ok_or("missing kind")?)
        .ok_or("unknown delivery kind")?;
    if meta["auto_verify_capability"] != scope.capability
        && !meta["capabilities"].as_array().is_some_and(|a| {
            a.iter()
                .any(|v| v.as_str() == Some(scope.capability.as_str()))
        })
    {
        return Err("capability not declared for delivery kind");
    }
    let digest = hex::encode(Sha256::digest(
        d["content"].as_str().ok_or("missing content")?.as_bytes(),
    ));
    if d["content_sha256"] != digest {
        return Err("content digest mismatch");
    }
    // Keep identity stable across retries. Changed bytes under an existing ID
    // must conflict at the queue, not silently create another execution.
    let key = json!([
        scope.host,
        scope.project_id,
        delivery_id,
        scope.capability,
        scope.environment_id
    ]);
    let request_id = format!("shadow-{:x}", Sha256::digest(key.to_string().as_bytes()));
    Ok(
        json!({"schema_version":1,"request_id":request_id,"project_id":scope.project_id,
        "bench_id":scope.bench_id,"work_id":d["work_id"],"work_version":d["version"],
        "manifest_version":manifest.version,"delivery_id":delivery_id,"capability":scope.capability,
        "environment_id":scope.environment_id,"content_sha256":digest}),
    )
}

fn origin(raw: &str) -> Result<String> {
    let url = reqwest::Url::parse(raw).map_err(|_| "invalid Host origin")?;
    let local = matches!(url.host_str(), Some("127.0.0.1" | "[::1]"));
    if !(url.scheme() == "https" || (local && url.scheme() == "http"))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("expected HTTPS origin or loopback HTTP");
    }
    Ok(url.origin().ascii_serialization())
}

// Use files for both pipes so even a stuck child cannot block us before wait_timeout.
fn invoke(scope: &Scope, op: &str, request: &Value) -> Result<Value> {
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

fn reconcile(request: &Value, view: &Value) -> Result<Value> {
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
    if remote && specialized(&scope.capability) && !scope.send_lean_payload {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> (Scope, Value, Value) {
        let scope = Scope {
            host: "https://host.invalid".into(),
            project_id: "alpha".into(),
            bench_id: "bench".into(),
            capability: "example:probe".into(),
            environment_id: "env".into(),
            send_lean_payload: false,
            reference: None,
            verifier: "bin".into(),
            state_dir: "state".into(),
        };
        let mut d = json!({"project_id":"alpha","bench_id":"bench","delivery_id":"one","work_id":"probe","manifest_version":"1"});
        let mut w = d.clone();
        w["enabled"] = json!(true);
        w["status"] = json!("SUBMITTED");
        w["work_version"] = json!(1);
        w["manifest"] = json!({"schema_version":1,"bench_id":"bench","version":"1","display_name":"Test",
            "work_kinds":{"probe":{}},"delivery_kinds":{"report":{"auto_verify_capability":"example:probe"}}});
        d["version"] = json!(1);
        d["kind"] = json!("report");
        d["content"] = json!("abc");
        d["content_sha256"] = json!(hex::encode(Sha256::digest(b"abc")));
        d["review_status"] = json!("pending");
        (scope, d, w)
    }
    #[test]
    fn comparison_requires_a_terminal_verdict_and_never_promotes() {
        for (outcome, expected) in [
            (json!("passed"), "agrees"),
            (json!("failed"), "differs"),
            (json!("not_run"), "inconclusive"),
            (json!("infra_fault"), "inconclusive"),
            (Value::Null, "inconclusive"),
        ] {
            let mut result = json!({"outcome":outcome, "verification_status":"unverified"});
            compare(&mut result, "passed");
            assert_eq!(result["comparison"], expected);
            assert_eq!(result["verification_status"], "unverified");
        }
    }

    #[test]
    fn scope_and_current_delivery_are_required() {
        let (mut scope, mut d, w) = sample();
        let req = envelope(&scope, "one", &d, &w).unwrap();
        assert_eq!(req.as_object().unwrap().len(), 11);
        for (field, value) in [
            ("enabled", json!(false)),
            ("delivery_id", json!("other")),
            ("work_version", json!(2)),
            ("project_id", json!("beta")),
        ] {
            let mut bad = w.clone();
            bad[field] = value;
            assert!(envelope(&scope, "one", &d, &bad).is_err());
        }
        d["content"] = json!("changed");
        assert!(envelope(&scope, "one", &d, &w).is_err());
        d["content_sha256"] = json!(hex::encode(Sha256::digest(b"changed")));
        assert_eq!(
            envelope(&scope, "one", &d, &w).unwrap()["request_id"],
            req["request_id"]
        );
        scope.capability = "example:other".into();
        assert!(envelope(&scope, "one", &d, &w).is_err());
    }
    #[test]
    fn offline_receipts_cannot_promote_or_rebind() {
        let (scope, d, w) = sample();
        let req = envelope(&scope, "one", &d, &w).unwrap();
        let last = json!({"attempt":1,"epoch":2,"lease_id":"lease-0000000000000001","worker_id":"worker","outcome":"not_run"});
        let mut receipt = req.clone();
        receipt
            .as_object_mut()
            .unwrap()
            .extend(last.as_object().unwrap().clone());
        receipt["trusted"] = json!(false);
        let view = json!({"request":req,"state":"completed","attempts":1,"attempt_history":[last],"receipt":receipt});
        assert_eq!(
            reconcile(&req, &view).unwrap()["verification_status"],
            "unverified"
        );
        for key in req.as_object().unwrap().keys() {
            let mut bad = view.clone();
            bad["receipt"][key] = Value::Null;
            assert!(reconcile(&req, &bad).is_err());
        }
        for (key, value) in [
            ("epoch", json!(1)),
            ("trusted", json!(true)),
            ("outcome", json!("passed")),
            ("lease_id", json!("other")),
        ] {
            let mut bad = view.clone();
            bad["receipt"][key] = value;
            assert!(reconcile(&req, &bad).is_err());
        }
    }
    #[test]
    fn only_canonical_origins_and_single_segments() {
        assert_eq!(
            origin("https://example.org/").unwrap(),
            "https://example.org"
        );
        assert!(origin("http://127.0.0.1:8080").is_ok());
        for url in [
            "http://example.org",
            "https://example.org/private",
            "https://user@example.org",
            "https://example.org?x",
        ] {
            assert!(origin(url).is_err());
        }
        assert!(!id("..") && !id("../other") && !id("%2e"));
    }
}
