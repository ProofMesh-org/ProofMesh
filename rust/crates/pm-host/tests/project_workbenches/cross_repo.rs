//! Cross-repository drill. The ordinary HTTP suite stays fixture-only.
use super::*;
use pm_service::account::sha256_hex;
use std::{collections::BTreeMap, fs, path::PathBuf};

const TARGET: &str = "/alpha/work/sample_spacing";
const PROBE_WORK: &str = "/alpha/work/probe";
const ROUNDS: usize = 3;
const CONCURRENCY: usize = 8;

fn dir() -> PathBuf {
    env::var_os("PM_WORKBENCH_TEST_DIR")
        .expect("run bash scripts/workbenches/run.sh")
        .into()
}

// Never pass the test harness environment, the Host URL or a credential to a bench.
fn bench(program: &str, args: &[String]) -> String {
    let output = Command::new("/usr/bin/timeout")
        .env_clear()
        .env("LANG", "C.UTF-8")
        .current_dir(dir())
        .arg("30s")
        .arg(dir().join(program))
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{program} failed: {}",
        output.status
    );
    String::from_utf8(output.stdout).unwrap()
}

fn excerpt(spec: &Value, params: &Value) -> String {
    assert_eq!(spec["max_n"], params["max_n"]);
    assert_eq!(spec["split"], params["split"]);
    assert_eq!(spec["config_sha256"], CONFIG_SHA256);
    let config = params["config"].as_str().unwrap();
    let raw = bench(
        "probe",
        &[
            "run".into(),
            format!("725/rust/crates/pm-parity-lab/tests/fixtures/{config}"),
            "--max-n".into(),
            spec["max_n"].to_string(),
            "--split".into(),
            spec["split"].as_str().unwrap().into(),
            "--timeout-secs".into(),
            params["timeout_secs"].to_string(),
        ],
    );
    let report: Value = serde_json::from_str(&raw).expect("725 report JSON");
    let mut fields = BTreeMap::new();
    for key in [
        "candidate_id",
        "config_sha256",
        "source_sha256",
        "split",
        "control_precondition_match",
        "rough_control_verdict",
        "proof_status",
        "deduction",
        "missing_inputs",
        "report_sha256",
    ] {
        fields.insert(key, report[key].clone());
    }
    let samples: Vec<_> = report["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["N"])
        .collect();
    fields.insert("samples", json!(samples));
    let text = serde_json::to_string_pretty(&fields).unwrap() + "\n";
    assert!(
        text == REPORT,
        "725 excerpt bytes differ from bench-725-report.json (including final LF)"
    );
    assert_eq!(sha256_hex(&text), CONTENT_SHA256, "725 excerpt SHA-256");
    assert_eq!(fields["proof_status"], "numerical");
    assert_eq!(fields["rough_control_verdict"], "negative_finding");
    text
}

// Eight concurrent clients per round, including retries after the first commit.
async fn replay(host: &Host, actor: &str, path: &str, body: &Value) -> Value {
    let mut first = None;
    for _ in 0..ROUNDS {
        let send = || host.post(actor, path, body, 200);
        let (a, b, c, d, e, f, g, h) = tokio::join!(
            send(),
            send(),
            send(),
            send(),
            send(),
            send(),
            send(),
            send()
        );
        let receipts: [Value; CONCURRENCY] = [a, b, c, d, e, f, g, h];
        for receipt in receipts {
            let original = first.get_or_insert_with(|| receipt.clone());
            assert_eq!(&receipt, original, "receipt mismatch at {path}");
        }
    }
    first.unwrap()
}

async fn claim(host: &Host, actor: &str, path: &str, work: &Value) -> Value {
    assert_eq!(work["status"], "OPEN");
    assert_eq!(work["verification_status"], "unverified");
    let lease = host
        .post(
            actor,
            &format!("{path}/claim"),
            &json!({
                "work_version":work["work_version"],"expected_epoch":work["lease_epoch"]
            }),
            200,
        )
        .await;
    assert_eq!(lease["holder_id"], actor);
    assert_eq!(lease["manifest_version"], work["manifest_version"]);
    lease
}

struct Submission {
    receipt: Value,
    delivery: Value,
    work: Value,
}

async fn submit(
    host: &Host,
    lease: &Value,
    kind: &str,
    evidence: &str,
    config: &str,
    content: &str,
) -> Submission {
    let actor = lease["holder_id"].as_str().unwrap();
    let work = lease["work_id"].as_str().unwrap();
    let body = json!({
        "work_version":lease["work_version"], "lease_epoch":lease["lease_epoch"],
        "request_id":kind, "kind":kind, "evidence_level":evidence, "content":content,
        "input_fingerprint":format!("sha256:{config}"), "config_sha256":config
    });
    let receipt = replay(
        host,
        actor,
        &format!("/alpha/work/{work}/deliveries"),
        &body,
    )
    .await;
    assert_eq!(receipt["version"], lease["work_version"]);
    assert_eq!(receipt["author_id"], actor);
    assert_eq!(
        receipt["content_sha256"],
        sha256_hex(content),
        "{kind} receipt digest"
    );
    let path = format!(
        "/alpha/deliveries/{}",
        receipt["delivery_id"].as_str().unwrap()
    );
    let pending = host.get("Plan", &path, 200).await;
    assert_eq!(pending["version"], receipt["version"]);
    assert_eq!(pending["review_status"], "pending");
    assert_eq!(pending["verification_status"], "unverified");
    assert_eq!(pending["content"], content);
    assert_eq!(pending["content_sha256"], receipt["content_sha256"]);
    assert_eq!(pending["evidence_level"], evidence);
    assert_eq!(pending["config_sha256"], config);
    assert_eq!(pending["input_fingerprint"], body["input_fingerprint"]);
    assert_eq!(pending["kind"], kind);
    let current = host.get("Plan", &format!("/alpha/work/{work}"), 200).await;
    assert_eq!(current["status"], "SUBMITTED");
    assert_eq!(current["verification_status"], "unverified");
    assert!(current["holder_id"].is_null());
    assert_eq!(current["delivery_id"], receipt["delivery_id"]);
    let events: Vec<_> = current["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| &e["event_kind"])
        .collect();
    assert_eq!(
        events,
        ["work.created", "work.claimed", "delivery.submitted"]
    );
    Submission {
        receipt,
        delivery: pending,
        work: current,
    }
}

async fn exercise(dsn: String, schema: String) {
    assert!(command(&dsn, &schema)
        .arg("--migrate")
        .status()
        .unwrap()
        .success());
    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    upstream.set_nonblocking(true).unwrap();
    let host = Host::start(&dsn, &schema, "health,projects", &upstream, true).await;
    let scenario: Value =
        serde_json::from_str(include_str!("../fixtures/bench-scenario.json")).unwrap();
    let manifest: Value = serde_json::from_str(PROBE).unwrap();
    projects(&host, &manifest).await;
    host.get("Author", "/beta", 404).await;
    let original = host.get("Author", PROBE_WORK, 200).await;
    assert_eq!(original["manifest"], manifest);
    let lease = claim(&host, "Author", PROBE_WORK, &original).await;
    let text = excerpt(&original["spec"], &scenario["probe"]);
    let receipt = submit(
        &host,
        &lease,
        "probe_report",
        "numerical",
        CONFIG_SHA256,
        &text,
    )
    .await
    .receipt;
    let id = receipt["delivery_id"].as_str().unwrap();
    let path = format!("/alpha/deliveries/{id}");

    // Simulate a non-author decision only for the exact known numerical fixture.
    let review = json!({"version":receipt["version"],"decision":"accepted",
        "note":"Synthetic negative finding. Numerical evidence only."});
    let accepted = host
        .post("Plan", &format!("{path}/review"), &review, 200)
        .await;
    assert_eq!(accepted["reviewer_id"], "Plan");
    assert_eq!(accepted["review_status"], "accepted");
    let work = json!({"work_id":"sample_spacing","kind":"theorem_node","bench_id":"lean4-proof",
        "manifest_version":"0.1.0","title":"Check sample spacing only","spec":scenario["target"],
        "source":{"delivery_id":id,"version":receipt["version"]}});
    replay(&host, "Plan", "/alpha/work", &work).await;
    let paused = host
        .call(
            "Plan",
            Method::PUT,
            BINDING,
            &json!({
                "expected_revision":1,"enabled":false
            }),
            200,
        )
        .await;
    assert_eq!(paused["enabled"], false);
    assert_eq!(
        host.get("Plan", "/beta/work/probe", 200).await["enabled"],
        true
    );
    let target = host.get("Ada", TARGET, 200).await;
    assert_eq!(
        target["manifest"],
        serde_json::from_str::<Value>(LEAN).unwrap()
    );
    assert_eq!(target["work_id"], "sample_spacing");
    assert_eq!(target["spec"], work["spec"]);
    let lease = claim(&host, "Ada", TARGET, &target).await;
    let source = &target["source"];
    assert_eq!(
        *source,
        json!({
            "project_id":"alpha","work_id":"probe","delivery_id":id,"version":receipt["version"],
            "evidence_level":"numerical","content_sha256":CONTENT_SHA256,"review_status":"accepted",
            "reviewer_id":"Plan","verification_status":"unverified"
        })
    );
    let original = host.get("Ada", PROBE_WORK, 200).await;
    assert_eq!(original["status"], "ACCEPTED");
    assert_eq!(original["verification_status"], "unverified");
    assert_eq!(original["enabled"], false);
    let path = format!(
        "/alpha/deliveries/{}",
        source["delivery_id"].as_str().unwrap()
    );
    let readback = host.get("Ada", &path, 200).await;
    assert_eq!(readback["review_note"], review["note"]);
    for field in [
        "project_id",
        "work_id",
        "delivery_id",
        "version",
        "evidence_level",
        "content_sha256",
        "review_status",
        "reviewer_id",
        "verification_status",
    ] {
        assert_eq!(source[field], readback[field], "source field {field}");
    }
    let body = readback["content"].as_str().unwrap();
    assert_eq!(sha256_hex(body), CONTENT_SHA256, "source readback digest");
    let report: Value = serde_json::from_str(body).unwrap();

    // The child receives just four integers from the accepted report.
    let samples: Vec<_> = report["samples"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_u64().unwrap().to_string())
        .collect();
    let lines = bench("plan", &samples);
    let children: BTreeMap<_, _> = lines
        .lines()
        .map(|line| line.split_once('\t').unwrap())
        .collect();
    assert_eq!(children.len(), 2);
    assert_eq!(
        children.values().copied().collect::<Vec<_>>().join(" ∧ "),
        target["spec"]["goal"]
    );
    let draft = json!({"children":children,"ready":false,"source_sha256":source["content_sha256"]})
        .to_string();
    assert_eq!(
        sha256_hex(&draft),
        scenario["plan_sha256"],
        "Lean draft SHA-256"
    );
    let config = sha256_hex(&target["spec"].to_string());
    let plan = submit(&host, &lease, "decomposition", "planning", &config, &draft).await;
    assert_eq!(host.get("Ada", &path, 200).await, readback);
    assert_eq!(host.get("Ada", TARGET, 200).await["source"], *source);
    assert_eq!(upstream.accept().unwrap_err().kind(), ErrorKind::WouldBlock);

    // Only stable, checked fields leave this disposable test. Omit generated IDs and times.
    let mut stable_source = source.clone();
    stable_source.as_object_mut().unwrap().remove("delivery_id");
    let result = json!({
        "manifests":{"725":{"version":original["manifest_version"],"sha256":sha256_hex(PROBE)},
            "lean4":{"version":target["manifest_version"],"sha256":sha256_hex(LEAN)}},
        "parameters":scenario["probe"], "config_sha256":report["config_sha256"],
        "report_sha256":report["report_sha256"], "verdict":report["rough_control_verdict"],
        "source":stable_source, "source_work":original["status"],
        "target":{"work_id":target["work_id"],"version":plan.receipt["version"],
            "initial":target["status"],"initial_verification":target["verification_status"],
            "work":plan.work["status"],"review":plan.delivery["review_status"],
            "verification":plan.delivery["verification_status"],"content_sha256":plan.receipt["content_sha256"]},
        "replay":{"requests_per_operation":ROUNDS*CONCURRENCY,"concurrency":CONCURRENCY,
            "operations":["probe_report","theorem_node","decomposition"]}
    });
    fs::write(dir().join("result.json"), result.to_string()).unwrap();
}

#[tokio::test]
#[ignore = "requires clean bench snapshots and a disposable cluster via scripts/workbenches/run.sh"]
async fn pinned_benches_over_http() {
    assert!(dir().join("plan").is_file());
    with_schema(exercise).await;
}
