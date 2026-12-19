//! #910. A third bench registers its vocabulary after both pinned benches
//! have already been used. There is no process restart or special route.

use super::{generate_entity_id, Host};
use reqwest::Method;
use serde_json::{json, Value};

// SHA-256 of the UTF-8 bytes of {"rows":[1,1,2]} (no trailing newline).
const INPUT: &str = "fce1376805e7bafec4fe6a6baf15d06f88b68dae5603724626c05159102b32d6";
const REPORT: &str = "2 distinct values in 3 rows.\n";
const DIGEST: &str = "5c15e80076b346617ecfc67964ad917f056cde2fe9ab9262b57bf79d4c83d8d4";
const SUBMIT: &str = "/alpha/work/count/deliveries";

pub(super) async fn exercise(host: &Host) {
    let bench = generate_entity_id("rows").unwrap();
    let work_kind = generate_entity_id("count").unwrap();
    let delivery_kind = generate_entity_id("summary").unwrap();
    let manifest = json!({
        "schema_version": 1, "bench_id": bench, "version": "v1",
        "display_name": "Synthetic row counts",
        "work_kinds": {(work_kind.clone()): {}},
        "delivery_kinds": {(delivery_kind.clone()): {"auto_accept_on_verify_pass": false}}
    });
    let binding = format!("/alpha/benches/{bench}");
    let register = json!({"expected_revision": 0, "enabled": true, "manifest": manifest});
    let mut work = json!({
        "work_id": "count", "bench_id": bench, "manifest_version": "v1",
        "kind": work_kind, "title": "Count distinct rows", "spec": {"rows": [1, 1, 2]}
    });
    host.post("Plan", "/alpha/work", &work, 404).await;
    let bound = host
        .call("Plan", Method::PUT, &binding, &register, 200)
        .await;
    host.post("Plan", "/beta/work", &work, 404).await;

    // A kind declared by the Lean bench must not leak into the new bench.
    let mut other = work.clone();
    other["kind"] = json!("theorem_node");
    assert_eq!(
        host.post("Plan", "/alpha/work", &other, 409).await["error"],
        "unsupported_work_kind"
    );
    host.post("Plan", "/alpha/work", &work, 200).await;
    work["work_id"] = json!("waiting-count");
    host.post("Plan", "/alpha/work", &work, 200).await;
    let detail = host.get("Author", "/alpha/work/count", 200).await;
    assert_eq!(detail["manifest"], manifest);
    assert_eq!(detail["spec"], work["spec"]);
    let claim = json!({"work_version": 1, "expected_epoch": 0});
    let lease = host
        .post("Author", "/alpha/work/count/claim", &claim, 200)
        .await;
    assert_eq!(lease["bench_id"], bench);
    let mut report = json!({
        "work_version": lease["work_version"], "lease_epoch": lease["lease_epoch"],
        "request_id": "count-result", "kind": "probe_report",
        "input_fingerprint": format!("sha256:{INPUT}"), "config_sha256": INPUT,
        "evidence_level": "observation", "content": REPORT
    });
    assert_eq!(
        host.post("Author", SUBMIT, &report, 409).await["error"],
        "unsupported_delivery_kind"
    );
    report["kind"] = json!(delivery_kind);
    let receipt = host.post("Author", SUBMIT, &report, 200).await;
    assert_eq!(receipt["content_sha256"], DIGEST);
    let target = accept(host, &receipt).await;

    let pause = json!({"expected_revision": bound["revision"], "enabled": false});
    host.call("Plan", Method::PUT, &binding, &pause, 200).await;
    work["work_id"] = json!("new-count");
    for (path, body) in [
        ("/alpha/work", &work),
        ("/alpha/work/waiting-count/claim", &claim),
    ] {
        assert_eq!(
            host.post("Plan", path, body, 409).await["error"],
            "bench_paused"
        );
    }
    assert_eq!(host.post("Author", SUBMIT, &report, 200).await, receipt);
    let origin = host.get("Ada", "/alpha/work/count", 200).await;
    assert_eq!(origin["status"], "ACCEPTED");
    assert_eq!(origin["events"].as_array().unwrap().len(), 4);
    read_source(host, &target, &delivery_kind).await;
}

async fn accept(host: &Host, receipt: &Value) -> Value {
    let target = json!({
        "work_id": "row-lemma", "bench_id": "lean4-proof", "manifest_version": "0.1.0",
        "kind": "theorem_node", "title": "Describe the count", "spec": {},
        "source": {"delivery_id": receipt["delivery_id"], "version": receipt["version"]}
    });
    assert_eq!(
        host.post("Plan", "/alpha/work", &target, 409).await["error"],
        "accepted_source_version_required"
    );
    let id = receipt["delivery_id"].as_str().unwrap();
    let review = format!("/alpha/deliveries/{id}/review");
    let decision =
        json!({"version": receipt["version"], "decision": "accepted", "note": "Recounted"});
    host.post("Author", &review, &decision, 403).await;
    host.post("Plan", &review, &decision, 200).await;
    target
}

async fn read_source(host: &Host, target: &Value, kind: &str) {
    host.post("Plan", "/beta/work", target, 404).await;
    host.post("Plan", "/alpha/work", target, 200).await;
    let work = host.get("Ada", "/alpha/work/row-lemma", 200).await;
    assert_eq!(work["status"], "OPEN");
    assert_eq!(work["verification_status"], "unverified");
    let source = &work["source"];
    assert_eq!(source["delivery_id"], target["source"]["delivery_id"]);
    assert_eq!(source["version"], target["source"]["version"]);
    assert_eq!(source["content_sha256"], DIGEST);
    let id = source["delivery_id"].as_str().unwrap();
    let path = format!("/alpha/deliveries/{id}");
    let delivery = host.get("Ada", &path, 200).await;
    for key in [
        "version",
        "content_sha256",
        "reviewer_id",
        "review_status",
        "verification_status",
        "evidence_level",
    ] {
        assert_eq!(delivery[key], source[key], "{key}");
    }
    assert_eq!(delivery["content"], REPORT);
    assert_eq!(delivery["config_sha256"], INPUT);
    assert_eq!(delivery["kind"], kind);
    assert_eq!(delivery["reviewer_id"], "Plan");
    assert_eq!(delivery["review_status"], "accepted");
    assert_eq!(delivery["evidence_level"], "observation");
    assert_eq!(delivery["verification_status"], "unverified");
}
