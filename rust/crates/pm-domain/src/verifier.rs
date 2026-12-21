//! Shared, I/O-free verification of the independent server's signed v1 receipt.
use crate::ExternalProof;
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

type Result<T> = std::result::Result<T, &'static str>;
pub fn id(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_:.".contains(&c))
}

pub fn check(view: &Value, request: &Value, key: &[u8], worker: &str) -> Result<Value> {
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

impl ExternalProof {
    pub fn request(&self) -> Value {
        json!({
            "schema_version": 1,
            "request_id": self.job.job_id,
            "project_id": "proofmesh",
            "bench_id": "lean4-proof",
            "manifest_version": "0.1.0",
            "work_id": self.job.node_id,
            "work_version": self.job.node_version,
            "delivery_id": self.job.job_id,
            "capability": "lean4:l1",
            "environment_id": self.environment,
            "content_sha256": hex::encode(Sha256::digest(self.source.as_bytes()))
        })
    }
}

/// Only the signed, request-bound path can produce a successful settlement.
pub struct CheckedReceipt {
    request: Value,
    signed: Value,
    status: Value,
}

pub enum Settlement {
    Finished(CheckedReceipt),
    LeaseLost,
    TimedOut,
}

impl Settlement {
    pub fn from_status(
        view: &Value,
        request: Value,
        key: &[u8],
        worker: &str,
    ) -> Result<Option<Self>> {
        let status = check(view, &request, key, worker)?;
        if matches!(status["state"].as_str(), Some("queued" | "leased")) {
            return Ok(None);
        }
        Ok(Some(Self::Finished(CheckedReceipt {
            request,
            signed: view["signed"].clone(),
            status,
        })))
    }

    /// Keep the original signed evidence private, separate from the job projection.
    pub fn into_result(self, proof: &ExternalProof) -> Result<(Value, Value)> {
        let receipt = match self {
            Self::LeaseLost => {
                return Ok((
                    json!({
                        "ok":false, "errors":["lease no longer active"], "retryable":false
                    }),
                    Value::Null,
                ))
            }
            Self::TimedOut => {
                return Ok((
                    json!({
                        "ok":false, "execution_class":"TRANSPORT",
                        "errors":["verification timed out"], "retryable":true
                    }),
                    Value::Null,
                ))
            }
            Self::Finished(receipt) => receipt,
        };
        if receipt.request != proof.request() {
            return Err("receipt does not match pending proof");
        }
        let result = if receipt.status["verification_status"] == "verified" {
            json!({"ok":true, "verified":true, "retryable":false})
        } else if receipt.status["outcome"] == "failed" {
            json!({"ok":false,"errors":["Lean proof rejected"],"retryable":false})
        } else {
            json!({"ok":false,"execution_class":"ENV_FAULT",
                "errors":["verification could not complete"],"retryable":true})
        };
        Ok((result, receipt.signed))
    }
}

fn valid_secret(value: &str) -> bool {
    value.len() >= 32 && value.bytes().all(|b| b.is_ascii_graphic())
}

pub fn validate_credentials(token: &str, key: &str, worker: &str) -> Result<()> {
    if !valid_secret(token) || !valid_secret(key) || token == key || !id(worker) {
        return Err("invalid credential configuration");
    }
    Ok(())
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
