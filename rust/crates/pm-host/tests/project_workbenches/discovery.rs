use super::{probe, Host, CONFIG_SHA256, CONTENT_SHA256, REPORT};
use reqwest::Method;
use serde_json::{json, Value};

pub(super) async fn exercise(host: &Host, manifest: &Value) {
    let empty = json!({"items":[], "next_after":null});
    assert_eq!(host.get("", "", 200).await, empty);
    host.get("Unknown", "", 401).await;
    host.get("Host", "", 403).await;
    host.get("Worker", "", 403).await;
    assert_eq!(host.get("Ada", "", 200).await, empty);
    host.post(
        "Plan",
        "",
        &json!({
            "project_id":"lab","title":"Member lab","members":["Ada"]
        }),
        200,
    )
    .await;
    let binding = json!({"expected_revision":0,"enabled":true,"manifest":manifest});
    host.call(
        "Plan",
        Method::PUT,
        "/lab/benches/parity-725",
        &binding,
        200,
    )
    .await;
    for id in ["first", "second"] {
        host.post("Plan", "/lab/work", &probe(id), 200).await;
    }

    // Admin and anonymous callers are not members; private projects stay hidden.
    assert_eq!(host.get("", "", 200).await, empty);
    assert_eq!(
        host.get("", "/lab", 404).await["error"],
        "project_resource_not_found"
    );
    assert_eq!(host.get("Admin", "", 200).await, empty);
    for path in ["/lab/work", "/lab/deliveries", "/absent/work"] {
        assert_eq!(
            host.get("Admin", path, 404).await["error"],
            "project_resource_not_found"
        );
    }
    for path in [
        "?limit=0",
        "?limit=51",
        "?limit=1&limit=2",
        "?after=",
        "?after=..",
        "?after=a%2Fb",
        "?actor=Plan",
        "?pending=true",
        "/lab/work?pending=false",
        "/lab/work?claimable=maybe",
        "/lab/deliveries?claimable=true",
    ] {
        assert_eq!(
            host.get("Ada", path, 400).await["error"],
            "invalid_project_query"
        );
    }
    assert_eq!(
        host.get("Ada", "/lab?limit=2", 400).await["error"],
        "unexpected_query"
    );
    assert_eq!(
        host.post("Plan", "/lab/work?limit=2", &probe("no"), 400)
            .await["error"],
        "unexpected_query"
    );

    // The participant knows no IDs. Build both writes from the lists and lease.
    let head = host
        .client
        .head(format!("{}?limit=1", host.base))
        .bearer_auth(format!("Ada-{}", host.secret))
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), 200);
    assert_eq!(head.headers()["cache-control"], "no-store");
    assert!(head.bytes().await.unwrap().is_empty());
    let projects = host.get("Ada", "?limit=50", 200).await;
    let project = &projects["items"][0];
    assert_eq!(project["visibility"], "private");
    assert!(project.get("members").is_none());
    let p = project["project_id"].as_str().unwrap();
    let available = format!("/{p}/work?claimable=true&limit=1");
    let page = host.get("Ada", &available, 200).await;
    let work = &page["items"][0];
    let w = work["work_id"].as_str().unwrap();
    assert_eq!(w, "first");
    assert_eq!(page["next_after"], w);
    assert_eq!(work["claimable"], true);
    assert!(work.get("spec").is_none() && work.get("events").is_none());
    let last = host
        .get("Ada", &format!("{available}&after={w}"), 200)
        .await;
    assert_eq!(last["items"][0]["work_id"], "second");
    assert_eq!(last["next_after"], Value::Null);
    assert_eq!(
        host.get("Ada", &format!("{available}&after=second"), 200)
            .await,
        empty
    );
    let claim = json!({"work_version":work["work_version"],"expected_epoch":work["lease_epoch"]});
    let lease = host
        .post("Ada", &format!("/{p}/work/{w}/claim"), &claim, 200)
        .await;
    assert_eq!(host.get("Ada", &available, 200).await, last);
    let report = json!({"work_version":lease["work_version"],"lease_epoch":lease["lease_epoch"],
        "request_id":"first-report","kind":"probe_report","input_fingerprint":"sample",
        "config_sha256":CONFIG_SHA256,"evidence_level":"numerical","content":REPORT});
    let receipt = host
        .post("Ada", &format!("/{p}/work/{w}/deliveries"), &report, 200)
        .await;

    // Pause blocks the remaining claim, but never hides pending or accepted history.
    host.call(
        "Plan",
        Method::PUT,
        &format!("/{p}/benches/parity-725"),
        &json!({"expected_revision":1,"enabled":false}),
        200,
    )
    .await;
    assert_eq!(host.get("Ada", &available, 200).await, empty);
    let all = host.get("Ada", &format!("/{p}/work"), 200).await;
    assert_eq!(all["items"][0]["delivery_id"], receipt["delivery_id"]);
    assert_eq!(all["items"][1]["status"], "OPEN");
    assert_eq!(all["items"][1]["claimable"], false);
    let pending = format!("/{p}/deliveries?pending=true");
    let inbox = host.get("Plan", &pending, 200).await;
    let summary = &inbox["items"][0];
    assert_eq!(summary["delivery_id"], receipt["delivery_id"]);
    assert_eq!(summary["content_sha256"], CONTENT_SHA256);
    assert_eq!(summary["verification_status"], "unverified");
    assert_eq!(summary.get("review_failure_class"), Some(&Value::Null));
    for field in ["content", "review_note", "request_id", "input_fingerprint"] {
        assert!(summary.get(field).is_none());
    }
    let path = format!(
        "/{p}/deliveries/{}",
        summary["delivery_id"].as_str().unwrap()
    );
    assert_eq!(host.get("Plan", &path, 200).await["content"], REPORT);
    let accept = json!({"version":summary["version"],"decision":"accepted","note":"Inspected"});
    host.post("Plan", &format!("{path}/review"), &accept, 200)
        .await;
    assert_eq!(host.get("Plan", &pending, 200).await, empty);
    let history = host.get("Ada", &format!("/{p}/deliveries"), 200).await;
    assert_eq!(history["items"][0]["review_status"], "accepted");
    assert_eq!(history["items"][0]["verification_status"], "unverified");
    assert_eq!(
        history["items"][0].get("review_failure_class"),
        Some(&Value::Null)
    );
    revision_classes(host, report).await;
}

async fn revision_classes(host: &Host, mut report: Value) {
    host.call(
        "Plan",
        Method::PUT,
        "/lab/benches/parity-725",
        &json!({"expected_revision":2,"enabled":true}),
        200,
    )
    .await;
    let cases = [
        ("STATEMENT_FALSE", true),
        ("STATEMENT_FALSE: synthetic counterexample", true),
        ("Please fix formatting", false),
        ("Not STATEMENT_FALSE: inconclusive", false),
        ("STATEMENT_FALSE_POSITIVE", false),
        ("STATEMENTXFALSE: similar spelling", false),
    ];
    for (epoch, (note, _)) in cases.iter().enumerate() {
        let version = epoch + 1;
        let claim = json!({"work_version":version,"expected_epoch":epoch});
        let lease = host
            .post("Ada", "/lab/work/second/claim", &claim, 200)
            .await;
        report["request_id"] = json!(format!("revision-{version}"));
        report["work_version"] = json!(version);
        report["lease_epoch"] = lease["lease_epoch"].clone();
        let receipt = host
            .post("Ada", "/lab/work/second/deliveries", &report, 200)
            .await;
        let id = receipt["delivery_id"].as_str().unwrap();
        let review = json!({"version":version,"decision":"needs_revision","note":note});
        host.post(
            "Plan",
            &format!("/lab/deliveries/{id}/review"),
            &review,
            200,
        )
        .await;
    }
    let page = host.get("Ada", "/lab/deliveries?limit=50", 200).await;
    let revisions = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["work_id"] == "second");
    assert_eq!(revisions.clone().count(), cases.len());
    for item in revisions {
        let version = item["version"].as_u64().unwrap() as usize;
        let expected = cases[version - 1].1.then_some("STATEMENT_FALSE");
        assert_eq!(
            item.get("review_failure_class"),
            Some(&json!(expected)),
            "{item}"
        );
        assert_eq!(item["review_status"], "needs_revision");
        assert_eq!(item["verification_status"], "unverified");
        assert_eq!(item["is_current"], false);
        assert!(item.get("review_note").is_none());
    }
}
