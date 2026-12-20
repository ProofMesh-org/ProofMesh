//! Read-only status projection. A valid result never changes PM acceptance by itself.
use super::{id, limited_json, origin, Client, Result};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;

fn check(view: &Value, request: &Value, key: &[u8], worker: &str) -> Result<Value> {
    if view["request"] != *request {
        return Err("unexpected verification request");
    }
    let state = view["state"].as_str().ok_or("missing verification state")?;
    let mut result = json!({"request_id":request["request_id"],"state":state,"verification_status":"unverified"});
    if matches!(state, "leased" | "queued" | "exhausted") && view["signed"].is_null() {
        return Ok(result);
    }
    if state != "completed" {
        return Err("unexpected verification state");
    }
    let payload = view["signed"]["payload"]
        .as_str()
        .ok_or("missing receipt")?;
    let tag =
        hex::decode(view["signed"]["mac"].as_str().ok_or("missing mac")?).map_err(|_| "bad mac")?;
    let mut mac = Hmac::<Sha256>::new_from_slice(key).map_err(|_| "invalid receipt key")?;
    mac.update(b"pm-verifier-v1\n");
    mac.update(payload.as_bytes());
    mac.verify_slice(&tag)
        .map_err(|_| "unauthenticated receipt")?;
    let receipt: Value = serde_json::from_str(payload).map_err(|_| "invalid receipt")?;
    let fields = request.as_object().ok_or("invalid request")?;
    if fields.len() != 11
        || !fields.iter().all(|(k, v)| receipt.get(k) == Some(v))
        || receipt["worker_id"] != worker
        || receipt["epoch"].as_u64().unwrap_or_default() == 0
        || !receipt["lease_id"].as_str().is_some_and(id)
        || receipt["attempt"].as_u64().unwrap_or_default() == 0
        || receipt["attempt"] != view["attempts"]
    {
        return Err("unexpected receipt binding");
    }
    result["outcome"] = receipt["outcome"].clone();
    match (receipt["outcome"].as_str(), receipt["trusted"].as_bool()) {
        (Some("passed"), Some(true))
            if receipt["failure_class"].is_null() && request["capability"] == "lean4:l1" =>
        {
            result["verification_status"] = json!("verified");
        }
        (Some("failed"), Some(true)) if receipt["failure_class"] == "proof_rejected" => {}
        (Some("not_run" | "infra_fault"), Some(false)) => {}
        _ => return Err("unexpected receipt trust or outcome"),
    }
    Ok(result)
}

fn valid_secret(value: &str) -> bool {
    value.len() >= 32 && value.bytes().all(|b| b.is_ascii_graphic())
}

fn validate_credentials(token: &str, key: &str, worker: &str) -> Result<()> {
    if !valid_secret(token) || !valid_secret(key) || token == key || !id(worker) {
        return Err("invalid credential configuration");
    }
    Ok(())
}

pub(super) fn call(client: &Client, op: &str, request: &Value) -> Result<Value> {
    let env = |k| std::env::var(k).map_err(|_| "missing independent verifier configuration");
    let base = origin(&env("PM_VERIFY_URL")?)?;
    let token = env("PM_VERIFY_SUBMIT_TOKEN")?;
    let worker = env("PM_VERIFY_WORKER_ID")?;
    let key = env("PM_VERIFY_RECEIPT_KEY")?;
    validate_credentials(&token, &key, &worker)?;
    let body = if op == "enqueue" {
        request.clone()
    } else {
        json!({"request_id":request["request_id"]})
    };
    let response = client
        .post(format!("{base}/v1/{op}"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .and_then(|r| r.error_for_status())
        .map_err(|_| "independent verifier unavailable or request rejected")?;
    let reply = limited_json(response, 262144)?;
    if op == "enqueue" {
        Ok(reply)
    } else {
        check(&reply, request, key.as_bytes(), &worker)
    }
}

#[test]
fn rejects_invalid_mac_and_every_rebound_field() {
    let req = json!({"schema_version":1,"request_id":"job","project_id":"alpha","bench_id":"lean","manifest_version":"1","work_id":"w","work_version":1,"delivery_id":"d","environment_id":"env","content_sha256":"a".repeat(64),"capability":"lean4:l1"});
    let mut r = req.clone();
    r.as_object_mut().unwrap().extend(json!({"lease_id":"lease-0000000000000001","epoch":1,"attempt":1,"trusted":true,"worker_id":"trusted","outcome":"passed"}).as_object().unwrap().clone());
    let key = [1; 32];
    let sign = |r: &Value| {
        let payload = r.to_string();
        let mut mac = Hmac::<Sha256>::new_from_slice(&key).unwrap();
        mac.update(b"pm-verifier-v1\n");
        mac.update(payload.as_bytes());
        json!({"state":"completed","attempts":1,"request":req,"signed":{"payload":payload,"mac":hex::encode(mac.finalize().into_bytes())}})
    };
    assert_eq!(
        check(&sign(&r), &req, &key, "trusted").unwrap()["verification_status"],
        "verified"
    );
    assert!(check(&sign(&r), &req, &[0; 32], "trusted").is_err());
    for field in req.as_object().unwrap().keys() {
        let mut bad = r.clone();
        bad[field] = Value::Null;
        assert!(check(&sign(&bad), &req, &key, "trusted").is_err());
    }
    r["trusted"] = json!(false);
    assert!(check(&sign(&r), &req, &key, "trusted").is_err());
}

#[test]
fn rejects_whitespace_and_control_chars_in_credentials() {
    let good_token = "a".repeat(32);
    let good_key = "b".repeat(32);
    assert!(validate_credentials(&good_token, &good_key, "worker-1").is_ok());
    assert!(validate_credentials(&good_token, &good_token, "worker-1").is_err());
    for bad in [
        format!("{} ", "a".repeat(32)),
        format!("{}\n", "a".repeat(32)),
        format!("{}\r", "a".repeat(32)),
        format!("{}\t", "a".repeat(32)),
        format!("{}\0", "a".repeat(32)),
        "short".into(),
    ] {
        assert!(validate_credentials(&bad, &good_key, "worker-1").is_err());
        assert!(validate_credentials(&good_token, &bad, "worker-1").is_err());
    }
}
