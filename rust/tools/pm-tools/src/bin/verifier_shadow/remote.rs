//! Read-only status projection. A valid result never changes PM acceptance by itself.
use super::{limited_json, origin, Client, Result};
use pm_domain::verifier::{check, validate_credentials};
use serde_json::{json, Value};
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
