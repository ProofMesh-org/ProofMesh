use super::{probe, Host, BINDING, LEAN};
use reqwest::Method;
use serde_json::{json, Value};

pub(super) async fn projects(host: &Host, probe_manifest: &Value) {
    let alpha = json!({"project_id":"alpha","title":"Alpha","members":["Author","Ada","Worker"]});
    host.post("", "", &alpha, 401).await;
    assert_eq!(
        host.post("Host", "", &alpha, 403).await["error"],
        "named_member_required"
    );
    host.post("Ada", "", &alpha, 403).await;
    assert_eq!(host.post("Plan", "", &alpha, 200).await["owner_id"], "Plan");
    host.post(
        "Plan",
        "",
        &json!({"project_id":"beta","title":"Beta"}),
        200,
    )
    .await;
    host.get("Worker", "/alpha", 403).await;
    host.get("Ada", "/beta", 404).await;
    host.get("Ada", "/alpha?actor=Plan", 400).await;
    host.get("Plan", "/alpha/unknown", 404).await;

    let lean: Value = serde_json::from_str(LEAN).unwrap();
    let binding = json!({"expected_revision":0,"enabled":true,"manifest":probe_manifest});
    host.call("Author", Method::PUT, BINDING, &binding, 403)
        .await;
    let mut invalid = binding.clone();
    invalid["manifest"]["delivery_kinds"]["probe_report"]["auto_accept_on_verify_pass"] =
        json!(true);
    host.call("Plan", Method::PUT, BINDING, &invalid, 400).await;
    let mut invalid = binding.clone();
    invalid["manifest"]["delivery_kinds"]["probe_report"]["capabilities"] =
        json!(["lab725:holdout-check"]);
    host.call("Plan", Method::PUT, BINDING, &invalid, 400).await;
    let mut invalid = binding.clone();
    invalid["manifest"]["delivery_kinds"]["probe_report"]["capabilites"] =
        json!(["lab725:typo-check"]);
    host.call("Plan", Method::PUT, BINDING, &invalid, 400).await;
    for p in ["alpha", "beta"] {
        for manifest in [probe_manifest, &lean] {
            let path = format!("/{p}/benches/{}", manifest["bench_id"].as_str().unwrap());
            let body = json!({"expected_revision":0,"enabled":true,"manifest":manifest});
            assert_eq!(
                host.call("Plan", Method::PUT, &path, &body, 200).await["revision"],
                1
            );
        }
        host.post("Plan", &format!("/{p}/work"), &probe("probe"), 200)
            .await;
    }
    host.call("Plan", Method::PUT, BINDING, &binding, 409).await;
    host.post("Ada", "/alpha/work", &probe("waiting"), 403)
        .await;
    host.post("Plan", "/alpha/work", &probe("waiting"), 200)
        .await;
    let mut wrong_kind = probe("wrong-kind");
    wrong_kind["kind"] = json!("theorem_node");
    assert_eq!(
        host.post("Plan", "/alpha/work", &wrong_kind, 409).await["error"],
        "unsupported_work_kind"
    );
    let mut invalid = probe("extra");
    invalid["author_id"] = json!("Plan");
    host.post("Plan", "/alpha/work", &invalid, 400).await;
    let oversized = json!({"padding":"x".repeat(129 * 1024)});
    host.post("Plan", "/alpha/work", &oversized, 413).await;
}

pub(super) async fn knowledge_entries(host: &Host) {
    let path = "/alpha/knowledge";
    let first = json!({
        "entry_id": "barrier-1",
        "kind": "barrier",
        "title": "Parity barrier notes",
        "content": "Vaughan toolkit barrier with omega estimates",
        "tags": ["vaughan", "barrier"],
        "metadata": {"toolkit": "vaughan", "revision": 2}
    });
    host.post("Ada", path, &first, 403).await;
    let first_receipt = host.post("Plan", path, &first, 200).await;
    assert_eq!(first_receipt["entry_id"], "barrier-1");
    assert_eq!(host.post("Plan", path, &first, 200).await, first_receipt);

    let mut conflict = first.clone();
    conflict["content"] = json!("changed after the original receipt");
    assert_eq!(
        host.post("Plan", path, &conflict, 409).await["error"],
        "knowledge_entry_conflict"
    );

    let second = json!({
        "entry_id": "case-1",
        "kind": "case",
        "title": "Reflection case",
        "content": "uses Vaughan reflected shift",
        "tags": ["vaughan", "case"]
    });
    let receipt = host.post("Plan", path, &second, 200).await;
    assert_eq!(receipt["metadata"], json!({}));
    let third = json!({
        "entry_id": "lemma-1",
        "kind": "lemma",
        "title": "Helper lemma",
        "content": "omega bound lemma",
        "tags": ["omega"],
        "metadata": {"source": "synthetic"}
    });
    host.post("Plan", path, &third, 200).await;

    let list = host.get("Ada", path, 200).await;
    let ids: Vec<&str> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["entry_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["barrier-1", "case-1", "lemma-1"]);
    assert_eq!(list["next_after"], Value::Null);
    assert!(list["items"][0].get("content").is_none());
    assert!(list["items"][0]["content_preview"]
        .as_str()
        .unwrap()
        .contains("Vaughan"));

    let by_kind = host.get("Ada", "/alpha/knowledge?kind=case", 200).await;
    assert_eq!(by_kind["items"].as_array().unwrap().len(), 1);
    assert_eq!(by_kind["items"][0]["entry_id"], "case-1");
    let by_tag = host.get("Ada", "/alpha/knowledge?tag=vaughan", 200).await;
    assert_eq!(by_tag["items"].as_array().unwrap().len(), 2);
    let by_query = host.get("Ada", "/alpha/knowledge?q=Vaughan", 200).await;
    assert_eq!(by_query["items"].as_array().unwrap().len(), 2);
    // #1031: q is full-text only (index-backed); bare substrings no longer match.
    let substring = host.get("Ada", "/alpha/knowledge?q=Vaugh", 200).await;
    assert_eq!(substring["items"].as_array().unwrap().len(), 0);
    let scoped = host
        .get("Ada", "/alpha/knowledge?q=Vaughan&kind=case", 200)
        .await;
    assert_eq!(scoped["items"].as_array().unwrap().len(), 1);
    assert_eq!(scoped["items"][0]["entry_id"], "case-1");

    let first_page = host.get("Ada", "/alpha/knowledge?limit=1", 200).await;
    assert_eq!(first_page["items"][0]["entry_id"], "barrier-1");
    assert_eq!(first_page["next_after"], "barrier-1");
    let second_page = host
        .get("Ada", "/alpha/knowledge?limit=1&after=barrier-1", 200)
        .await;
    assert_eq!(second_page["items"][0]["entry_id"], "case-1");
    assert_eq!(second_page["next_after"], "case-1");

    let detail = host.get("Ada", "/alpha/knowledge/case-1", 200).await;
    assert_eq!(detail["content"], second["content"]);
    assert_eq!(detail["metadata"], json!({}));
    assert_eq!(
        host.get("Ada", "/beta/knowledge", 404).await["error"],
        "project_resource_not_found"
    );
    assert_eq!(
        host.get("Ada", "/alpha/knowledge/missing", 404).await["error"],
        "project_resource_not_found"
    );
    host.get("Ada", "/alpha/knowledge?claimable=true", 400)
        .await;
    host.get("Ada", "/alpha/knowledge?pending=true", 400).await;
    host.get("Ada", "/alpha/work?kind=barrier", 400).await;

    let mut unknown_field = second.clone();
    unknown_field["extra"] = json!(true);
    host.post("Plan", path, &unknown_field, 400).await;
    let mut bad_metadata = third.clone();
    bad_metadata["entry_id"] = json!("bad-meta");
    bad_metadata["metadata"] = json!(["not", "an", "object"]);
    assert_eq!(
        host.post("Plan", path, &bad_metadata, 400).await["error"],
        "invalid_project_request"
    );
}

pub(super) async fn pause_and_upgrade(host: &Host, original: &Value) {
    let claim = json!({"work_version":1,"expected_epoch":0});
    let lease = host
        .post("Author", "/alpha/work/probe/claim", &claim, 200)
        .await;
    assert_eq!(lease["holder_id"], "Author");
    assert_eq!(lease["lease_epoch"], 1);
    host.post("Ada", "/alpha/work/probe/claim", &claim, 409)
        .await;

    // Remove the old delivery kind. An existing lease must still use its pinned manifest.
    let mut upgrade = json!({"expected_revision":1,"enabled":false,"manifest":original});
    upgrade["manifest"]["delivery_kinds"] = json!({"replacement":{}});
    assert_eq!(
        host.call("Plan", Method::PUT, BINDING, &upgrade, 409).await["error"],
        "manifest_version_immutable"
    );
    upgrade["manifest"]["version"] = json!("0.2.0");
    assert_eq!(
        host.call("Plan", Method::PUT, BINDING, &upgrade, 200).await["revision"],
        2
    );
    let project = host.get("Ada", "/alpha", 200).await;
    let benches = project["benches"].as_array().unwrap();
    assert_eq!(benches.len(), 2);
    let paused = benches
        .iter()
        .find(|b| b["bench_id"] == "parity-725")
        .unwrap();
    assert_eq!(paused["enabled"], false);
    assert_eq!(paused["manifest"], upgrade["manifest"]);
    let lean = benches
        .iter()
        .find(|b| b["bench_id"] == "lean4-proof")
        .unwrap();
    assert_eq!(lean["enabled"], true);
    assert_eq!(lean["manifest_version"], "0.1.0");
    assert_eq!(
        host.post("Ada", "/alpha/work/waiting/claim", &claim, 409)
            .await["error"],
        "bench_paused"
    );
    assert_eq!(
        host.post("Plan", "/alpha/work", &probe("new"), 409).await["error"],
        "bench_paused"
    );
    let other = host
        .post("Plan", "/beta/work/probe/claim", &claim, 200)
        .await;
    assert_eq!(other["manifest_version"], "0.1.0");
    assert_eq!(
        host.get("Ada", "/alpha/work/probe", 200).await["manifest"],
        *original
    );
}
