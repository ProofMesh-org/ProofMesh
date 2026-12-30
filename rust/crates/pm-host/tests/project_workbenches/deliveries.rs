use super::{Host, CONFIG_SHA256, CONTENT_SHA256, REPORT, REPORTS};
use serde_json::{json, Value};

pub(super) async fn deliver(host: &Host, report: &Value) -> Value {
    host.post("Ada", REPORTS, report, 409).await;
    for (key, value, status) in [
        ("work_version", json!(2), 409),
        ("lease_epoch", json!(2), 409),
        ("kind", json!("replacement"), 409),
        ("config_sha256", json!("invalid"), 400),
        ("verification_status", json!("verified"), 400),
    ] {
        let mut invalid = report.clone();
        invalid[key] = value;
        host.post("Author", REPORTS, &invalid, status).await;
    }
    let (receipt, replay) = tokio::join!(
        host.post("Author", REPORTS, report, 200),
        host.post("Author", REPORTS, report, 200)
    );
    assert_eq!(receipt, replay);
    assert_eq!(receipt["content_sha256"], CONTENT_SHA256);
    assert_eq!(receipt["author_id"], "Author");
    assert_eq!(receipt["manifest_version"], "0.1.0");
    assert_eq!(receipt["version"], 1);
    let mut changed = report.clone();
    changed["content"] = json!("different");
    assert_eq!(
        host.post("Author", REPORTS, &changed, 409).await["error"],
        "request_id_conflict"
    );
    receipt
}

pub(super) async fn review_and_link(host: &Host, id: &str) {
    let path = format!("/alpha/deliveries/{id}");
    let review = format!("{path}/review");
    let accept = json!({"version":1,"decision":"accepted","note":"Sample inspected"});
    let mut theorem = json!({"work_id":"theorem","bench_id":"lean4-proof","manifest_version":"0.1.0",
        "kind":"theorem_node","title":"Formalize the hypothesis","spec":{},
        "source":{"delivery_id":id,"version":1}});
    assert_eq!(
        host.get("Ada", &path, 200).await["review_status"],
        "pending"
    );
    host.post("Plan", "/alpha/work", &theorem, 409).await;
    host.post("Ada", &review, &accept, 403).await;
    let mut stale = accept.clone();
    stale["version"] = json!(2);
    assert_eq!(
        host.post("Plan", &review, &stale, 409).await["error"],
        "delivery_version_changed"
    );
    assert_eq!(
        host.post("Author", &review, &accept, 403).await["error"],
        "self_review_forbidden"
    );
    let accepted = host.post("Plan", &review, &accept, 200).await;
    assert_eq!(host.post("Plan", &review, &accept, 200).await, accepted);
    let delivery = host.get("Ada", &path, 200).await;
    assert_eq!(delivery["content"], REPORT);
    assert_eq!(delivery["evidence_level"], "numerical");
    assert_eq!(delivery["config_sha256"], CONFIG_SHA256);
    assert_eq!(
        delivery["input_fingerprint"],
        format!("sha256:{CONFIG_SHA256}")
    );
    assert_eq!(delivery["review_status"], "accepted");
    assert_eq!(delivery["review_note"], accept["note"]);
    assert_eq!(delivery["verification_status"], "unverified");

    // Even the owner of both projects cannot link alpha's accepted result in beta.
    host.get("Plan", &format!("/beta/deliveries/{id}"), 404)
        .await;
    host.post("Plan", "/beta/work", &theorem, 404).await;
    theorem["source"]["version"] = json!(2);
    host.post("Plan", "/alpha/work", &theorem, 409).await;
    theorem["source"]["version"] = json!(1);
    let (link, replay) = tokio::join!(
        host.post("Plan", "/alpha/work", &theorem, 200),
        host.post("Plan", "/alpha/work", &theorem, 200)
    );
    assert_eq!(link, replay);
    // One decomposition delivery may fan out to multiple child work items.
    theorem["work_id"] = json!("theorem-two");
    host.post("Plan", "/alpha/work", &theorem, 200).await;
    let available = host.get("Ada", "/alpha/work?claimable=true", 200).await;
    let target = &available["items"][0];
    assert_eq!(target["work_id"], "theorem");
    assert_eq!(target["source_delivery_id"], id);
    assert_eq!(target["source_version"], 1);
    let detail = format!("/alpha/work/{}", target["work_id"].as_str().unwrap());
    let work = host.get("Ada", &detail, 200).await;
    let source = format!(
        "/alpha/deliveries/{}",
        target["source_delivery_id"].as_str().unwrap()
    );
    assert_eq!(host.get("Ada", &source, 200).await["content"], REPORT);
    assert_eq!(work["status"], "OPEN");
    assert_eq!(work["verification_status"], "unverified");
    assert_eq!(work["events"].as_array().unwrap().len(), 1);
    assert_eq!(
        work["source"],
        json!({"project_id":"alpha","work_id":"probe","delivery_id":id,
        "version":1,"content_sha256":CONTENT_SHA256,"evidence_level":"numerical",
        "verification_status":"unverified","review_status":"accepted","reviewer_id":"Plan"})
    );

    // The other bench must remain operational throughout the pause.
    let claim = json!({"work_version":1,"expected_epoch":0});
    let lease = host
        .post("Ada", "/alpha/work/theorem/claim", &claim, 200)
        .await;
    assert_eq!(lease["bench_id"], "lean4-proof");
    assert_eq!(lease["holder_id"], "Ada");

    // A merge work item can reference multiple accepted child deliveries.
    let second_work = json!({
        "work_id": "z-second-proof",
        "bench_id": "lean4-proof",
        "manifest_version": "0.1.0",
        "kind": "theorem_node",
        "title": "Second child proof",
        "spec": {}
    });
    host.post("Plan", "/alpha/work", &second_work, 200).await;
    host.post(
        "Ada",
        "/alpha/work/z-second-proof/claim",
        &json!({"work_version":1,"expected_epoch":0}),
        200,
    )
    .await;
    let second_report = json!({
        "work_version": 1,
        "lease_epoch": 1,
        "request_id": "r-second",
        "kind": "leaf_proof",
        "input_fingerprint": format!("sha256:{CONFIG_SHA256}"),
        "config_sha256": CONFIG_SHA256,
        "evidence_level": "numerical",
        "content": "second accepted child proof"
    });
    let second_receipt = host
        .post(
            "Ada",
            "/alpha/work/z-second-proof/deliveries",
            &second_report,
            200,
        )
        .await;
    let second_id = second_receipt["delivery_id"].as_str().unwrap();
    host.post(
        "Plan",
        &format!("/alpha/deliveries/{second_id}/review"),
        &json!({"version":1,"decision":"accepted","note":"Second child inspected"}),
        200,
    )
    .await;

    let merge = json!({
        "work_id": "z-merge-proof",
        "bench_id": "lean4-proof",
        "manifest_version": "0.1.0",
        "kind": "theorem_node",
        "title": "Merge child proofs",
        "spec": {},
        "sources": [
            {"delivery_id": second_id, "version": 1},
            {"delivery_id": id, "version": 1}
        ]
    });
    let merge_receipt = host.post("Plan", "/alpha/work", &merge, 200).await;
    assert_eq!(merge_receipt["sources"].as_array().unwrap().len(), 2);
    assert_eq!(
        host.post("Plan", "/alpha/work", &merge, 200).await,
        merge_receipt
    );
    let merge_detail = host.get("Ada", "/alpha/work/z-merge-proof", 200).await;
    let merge_sources = merge_detail["sources"].as_array().unwrap();
    assert_eq!(merge_sources.len(), 2);
    assert!(merge_sources
        .iter()
        .all(|source| source["review_status"] == "accepted"));
    assert_eq!(
        merge_detail["source"]["delivery_id"],
        merge_receipt["sources"][0]["delivery_id"]
    );
    // #1031: the work list carries the same source set as the detail view.
    let listed = host.get("Ada", "/alpha/work?after=z-merge-proo", 200).await;
    let merge_row = &listed["items"][0];
    assert_eq!(merge_row["work_id"], "z-merge-proof");
    let listed_sources: Vec<(Value, Value)> = merge_row["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["delivery_id"].clone(), s["version"].clone()))
        .collect();
    let detail_sources: Vec<(Value, Value)> = merge_sources
        .iter()
        .map(|s| (s["delivery_id"].clone(), s["version"].clone()))
        .collect();
    assert_eq!(listed_sources, detail_sources);

    let mut both = merge.clone();
    both["work_id"] = json!("bad-both");
    both["source"] = json!({"delivery_id": id, "version": 1});
    assert_eq!(
        host.post("Plan", "/alpha/work", &both, 400).await["error"],
        "invalid_project_request"
    );
    let mut duplicate_sources = merge.clone();
    duplicate_sources["work_id"] = json!("bad-duplicate");
    duplicate_sources["sources"] = json!([
        {"delivery_id": id, "version": 1},
        {"delivery_id": id, "version": 1}
    ]);
    assert_eq!(
        host.post("Plan", "/alpha/work", &duplicate_sources, 400)
            .await["error"],
        "invalid_project_request"
    );
}
