use super::{id, limited_json, Result, Scope};
use pm_domain::projects::BenchManifest;
use reqwest::blocking::Client;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(super) fn get(client: &Client, url: &str, token: &str) -> Result<Value> {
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

pub(super) fn envelope(scope: &Scope, delivery_id: &str, d: &Value, w: &Value) -> Result<Value> {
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

pub(super) fn origin(raw: &str) -> Result<String> {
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
