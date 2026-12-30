use super::{compare, envelope, id, origin, reconcile, Scope};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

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
